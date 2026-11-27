use wa_domain::*;

fn label(s: &str) -> AccountLabel {
    AccountLabel::parse(s).unwrap()
}

fn facts_with_chat_aliases(aliases: &[&str]) -> EventFacts {
    EventFacts {
        account: label("work"),
        event_type: EventType::MessageReceived,
        chat_aliases: aliases.iter().map(|s| s.to_string()).collect(),
        sender_aliases: vec!["15550001111".into()],
    }
}

fn filter_chat(raw: &str) -> EventFilter {
    EventFilter {
        chats: Some(vec![ChatRef::parse(raw).unwrap()]),
        ..EventFilter::default()
    }
}

fn message_with_text(text: &str) -> IncomingMessage {
    IncomingMessage {
        account: label("work"),
        chat: "919999999999@s.whatsapp.net".into(),
        chat_alt: Some("123@lid".into()),
        sender: "919999999999@s.whatsapp.net".into(),
        sender_alt: None,
        id: "MSG1".into(),
        ts_ms: 1,
        from_me: false,
        is_group: false,
        display_name: Some("secret-name".into()),
        kind: MessageKind::Text,
        text: Some(text.into()),
        quoted_id: None,
        media: Some(MediaMeta {
            mime: "image/png".into(),
            size: 3,
            media_ref: vec![42, 43, 44],
        }),
        origin: Origin::Live,
        ephemeral_secs: None,
    }
}

fn view() -> MessageView {
    MessageView {
        account: label("work"),
        chat: "919999999999@s.whatsapp.net".into(),
        sender: "919999999999@s.whatsapp.net".into(),
        id: "MSG1".into(),
        ts_ms: 1,
        from_me: false,
        kind: MessageKind::Text,
        state: ContentState::Present,
        external_untrusted: ExternalContent {
            display_name: Some("secret-name".into()),
            text: Some("secret-text".into()),
            chat_name: Some("secret-chat".into()),
        },
    }
}

#[test]
fn account_label_rejects_paths() {
    assert!(AccountLabel::parse("../work").is_err());
    assert!(AccountLabel::parse("Work").is_err());
    assert!(AccountLabel::parse("work-2").is_ok());
    assert!(AccountLabel::parse("").is_err());
    assert!(AccountLabel::parse("-work").is_err());
    assert!(AccountLabel::parse(&"a".repeat(32)).is_ok());
    assert!(AccountLabel::parse(&"a".repeat(33)).is_err());
}

#[test]
fn account_label_deserialize_validates() {
    assert!(serde_json::from_str::<AccountLabel>("\"../work\"").is_err());
    assert_eq!(
        serde_json::from_str::<AccountLabel>("\"work\"")
            .unwrap()
            .as_str(),
        "work"
    );
}

#[test]
fn phone_forms_normalize() {
    for raw in ["+91 99999-99999", "919999999999", "(91) 99999 99999"] {
        assert_eq!(
            ChatRef::parse(raw).unwrap(),
            ChatRef::Phone("919999999999".into())
        );
    }
    assert_eq!(
        ChatRef::parse("919999999999@s.whatsapp.net").unwrap(),
        ChatRef::Phone("919999999999".into())
    );
}

#[test]
fn chat_ref_rejects_junk_and_keeps_jids() {
    assert!(ChatRef::parse("").is_err());
    assert!(ChatRef::parse("Abc123").is_err());
    assert!(ChatRef::parse("1abc").is_err());
    assert!(ChatRef::parse("+").is_err());
    assert!(ChatRef::parse("@lid").is_err());
    assert_eq!(
        ChatRef::parse("123@lid").unwrap(),
        ChatRef::Jid("123@lid".into())
    );
}

#[test]
fn chat_ref_wire_form_is_a_string_and_validates() {
    let phone = ChatRef::parse("+15551234567").unwrap();
    assert_eq!(serde_json::to_string(&phone).unwrap(), "\"15551234567\"");
    assert_eq!(
        serde_json::from_str::<ChatRef>("\"15551234567\"").unwrap(),
        phone
    );
    assert!(serde_json::from_str::<ChatRef>("\"a b\"").is_err());
}

#[test]
fn none_filter_matches_all_and_chat_uses_aliases() {
    let facts = facts_with_chat_aliases(&["919999999999", "123@lid"]);
    assert!(EventFilter::default().matches(&facts));
    assert!(filter_chat("+91 99999 99999").matches(&facts));
    assert!(filter_chat("123@lid").matches(&facts));
    assert!(!filter_chat("15551234567").matches(&facts));
}

#[test]
fn phone_matches_phone_jid_alias() {
    let facts = facts_with_chat_aliases(&["919999999999@s.whatsapp.net"]);
    assert!(filter_chat("+91 99999 99999").matches(&facts));
}

#[test]
fn filter_fields_and_together_and_values_or_together() {
    let facts = facts_with_chat_aliases(&["919999999999"]);
    let f = EventFilter {
        accounts: Some(vec![label("home"), label("work")]),
        types: Some(vec![EventType::MessageReceived]),
        senders: Some(vec![ChatRef::parse("15550001111").unwrap()]),
        ..filter_chat("919999999999")
    };
    assert!(f.matches(&facts));
    let wrong_type = EventFilter {
        types: Some(vec![EventType::MessageUpdated]),
        ..f.clone()
    };
    assert!(!wrong_type.matches(&facts));
    let wrong_account = EventFilter {
        accounts: Some(vec![label("home")]),
        ..f.clone()
    };
    assert!(!wrong_account.matches(&facts));
    let wrong_sender = EventFilter {
        senders: Some(vec![ChatRef::parse("15559999999").unwrap()]),
        ..f
    };
    assert!(!wrong_sender.matches(&facts));
}

#[test]
fn channel_filter_needs_chat_or_sender() {
    assert!(EventFilter::default().validate_for_channel().is_err());
    assert!(filter_chat("15551234567").validate_for_channel().is_ok());
    let senders_only = EventFilter {
        senders: Some(vec![ChatRef::parse("15551234567").unwrap()]),
        ..EventFilter::default()
    };
    assert!(senders_only.validate_for_channel().is_ok());
    assert_eq!(
        EventFilter::default().validate_for_channel(),
        Err(DomainError::ChannelFilterRequired)
    );
}

#[test]
fn empty_vec_fields_are_invalid() {
    let cases = [
        EventFilter {
            accounts: Some(vec![]),
            ..EventFilter::default()
        },
        EventFilter {
            chats: Some(vec![]),
            ..EventFilter::default()
        },
        EventFilter {
            senders: Some(vec![]),
            ..EventFilter::default()
        },
        EventFilter {
            types: Some(vec![]),
            ..EventFilter::default()
        },
    ];
    for f in cases {
        assert_eq!(f.validate(), Err(DomainError::InvalidFilter));
        assert_eq!(f.validate_for_channel(), Err(DomainError::InvalidFilter));
    }
    let empty_accounts_with_chat = EventFilter {
        accounts: Some(vec![]),
        ..filter_chat("15551234567")
    };
    assert_eq!(
        empty_accounts_with_chat.validate_for_channel(),
        Err(DomainError::InvalidFilter)
    );
    assert!(EventFilter::default().validate().is_ok());
}

#[test]
fn event_type_wire_names() {
    for (t, s) in [
        (EventType::MessageReceived, "message.received"),
        (EventType::MessageUpdated, "message.updated"),
        (EventType::AccountStatusChanged, "account.status_changed"),
    ] {
        assert_eq!(serde_json::to_string(&t).unwrap(), format!("\"{s}\""));
        assert_eq!(
            serde_json::from_str::<EventType>(&format!("\"{s}\"")).unwrap(),
            t
        );
    }
}

#[test]
fn account_status_round_trips() {
    let s = AccountStatus::TempBanned { until_ms: 5 };
    let json = serde_json::to_string(&s).unwrap();
    assert_eq!(serde_json::from_str::<AccountStatus>(&json).unwrap(), s);
    let c = serde_json::to_string(&AccountStatus::LoggedOut).unwrap();
    assert_eq!(
        serde_json::from_str::<AccountStatus>(&c).unwrap(),
        AccountStatus::LoggedOut
    );
}

#[test]
fn debug_redacts_message_text() {
    let m = message_with_text("secret-text");
    let dbg = format!("{m:?}");
    assert!(!dbg.contains("secret-text"));
    assert!(!dbg.contains("secret-name"));
    assert!(!dbg.contains("919999999999"));
    assert!(!dbg.contains("123@lid"));
    assert!(!dbg.contains("42, 43"));
    let input = format!("{:?}", SessionInput::Message(m));
    assert!(!input.contains("secret-text"));
    assert!(!input.contains("919999999999"));
}

#[test]
fn debug_redacts_views_records_and_mutations() {
    let v = view();
    for dbg in [
        format!("{v:?}"),
        format!("{:?}", v.external_untrusted),
        format!(
            "{:?}",
            EventRecord {
                seq: Seq(1),
                event_type: EventType::MessageReceived,
                account: label("work"),
                ts_ms: 1,
                message: Some(v.clone()),
                status: None,
            }
        ),
        format!(
            "{:?}",
            ChatView {
                account: label("work"),
                jid: "919999999999@s.whatsapp.net".into(),
                is_group: false,
                last_message_ms: None,
                external_untrusted: v.external_untrusted.clone(),
            }
        ),
        format!(
            "{:?}",
            SessionInput::Mutation(Mutation::Edit {
                account: label("work"),
                chat: "919999999999@s.whatsapp.net".into(),
                sender: "919999999999@s.whatsapp.net".into(),
                target_id: "MSG1".into(),
                text: "secret-text".into(),
            })
        ),
        format!(
            "{:?}",
            Mutation::Revoke {
                account: label("work"),
                chat: "919999999999@s.whatsapp.net".into(),
                sender: "919999999999@s.whatsapp.net".into(),
                target_id: "MSG1".into(),
            }
        ),
        format!("{:?}", facts_with_chat_aliases(&["919999999999"])),
    ] {
        for leak in ["secret-text", "secret-name", "secret-chat", "919999999999"] {
            assert!(!dbg.contains(leak), "{leak} leaked in {dbg}");
        }
    }
}

#[test]
fn chat_ref_debug_hides_number() {
    let dbg = format!("{:?}", ChatRef::parse("+91 99999 99999").unwrap());
    assert!(!dbg.contains("9999"));
    let dbg = format!("{:?}", filter_chat("15551234567"));
    assert!(!dbg.contains("5551234567"));
}

#[test]
fn identifier_schemas_are_plain_strings() {
    for schema in [
        schemars::schema_for!(AccountLabel),
        schemars::schema_for!(ChatRef),
    ] {
        let json = serde_json::to_value(&schema).unwrap();
        assert_eq!(json["type"], "string", "{json}");
    }
}

#[test]
fn chat_alias_text_rules() {
    for good in ["a", "lead-ravi", "vip2", "a-1-b", &"a".repeat(32)] {
        assert_eq!(ChatAlias::parse(good).unwrap().as_str(), good);
    }
    for bad in [
        "",
        "1lead",
        "-lead",
        "Lead",
        "lead_ravi",
        "lead ravi",
        "lead.ravi",
        "lead/ravi",
        "léad",
        &"a".repeat(33),
    ] {
        assert_eq!(
            ChatAlias::parse(bad),
            Err(DomainError::InvalidAlias),
            "{bad}"
        );
    }
}

#[test]
fn chat_ref_reads_aliases_after_jids_and_numbers() {
    assert_eq!(
        ChatRef::parse("lead-ravi").unwrap(),
        ChatRef::Alias {
            account: None,
            alias: ChatAlias::parse("lead-ravi").unwrap(),
        }
    );
    assert_eq!(
        ChatRef::parse("sales/lead-ravi").unwrap(),
        ChatRef::Alias {
            account: Some(label("sales")),
            alias: ChatAlias::parse("lead-ravi").unwrap(),
        }
    );
    // Numbers and JIDs keep their meaning.
    assert!(matches!(
        ChatRef::parse("+1 555 0100").unwrap(),
        ChatRef::Phone(_)
    ));
    assert!(matches!(
        ChatRef::parse("120363@g.us").unwrap(),
        ChatRef::Jid(_)
    ));
    assert!(matches!(
        ChatRef::parse("lead@lid").unwrap(),
        ChatRef::Jid(_)
    ));
    for bad in [
        "sales/",
        "/lead",
        "Sales/lead",
        "sales/Lead",
        "a/b/c",
        "sales/1x",
    ] {
        assert!(ChatRef::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn alias_refs_round_trip_and_never_match_a_chat() {
    for raw in ["lead-ravi", "sales/lead-ravi"] {
        let parsed = ChatRef::parse(raw).unwrap();
        assert!(parsed.is_alias());
        let wire = serde_json::to_string(&parsed).unwrap();
        assert_eq!(wire, format!("\"{raw}\""));
        assert_eq!(serde_json::from_str::<ChatRef>(&wire).unwrap(), parsed);
        assert!(!parsed.matches_alias(raw));
        assert!(!parsed.matches_alias("lead-ravi"));
    }
    // A filter naming an unresolved alias matches nothing.
    let facts = facts_with_chat_aliases(&["lead-ravi"]);
    assert!(!filter_chat("lead-ravi").matches(&facts));
    assert!(!format!("{:?}", ChatRef::parse("sales/lead-ravi").unwrap()).contains("ravi"));
}
