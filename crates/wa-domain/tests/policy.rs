use wa_domain::*;

fn a() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn other() -> AccountLabel {
    AccountLabel::parse("home").unwrap()
}

fn grant(accounts: Vec<AccountLabel>, can_send: bool) -> Grant {
    Grant {
        id: 1,
        project: "proj".into(),
        accounts,
        can_send,
    }
}

fn send_grant() -> Grant {
    grant(vec![a()], true)
}

fn no_send_grant() -> Grant {
    grant(vec![a()], false)
}

fn other_account_grant() -> Grant {
    grant(vec![other()], true)
}

fn decide_text(g: Grant, mode: SendMode, allowlisted: bool, text: &str) -> SendDecision {
    let account = a();
    decide_send(&SendContext {
        grant: &g,
        account: &account,
        mode,
        allowlisted,
        text,
    })
}

fn decide(g: Grant, mode: SendMode, allowlisted: bool) -> SendDecision {
    decide_text(g, mode, allowlisted, "hello")
}

#[test]
fn decisions_follow_grant_then_mode() {
    assert_eq!(
        decide(no_send_grant(), SendMode::Allowlist, true),
        SendDecision::Refuse(RefuseReason::NoSendPermission)
    );
    assert_eq!(
        decide(other_account_grant(), SendMode::Allowlist, true),
        SendDecision::Refuse(RefuseReason::AccountNotGranted)
    );
    assert_eq!(
        decide(send_grant(), SendMode::Off, true),
        SendDecision::Refuse(RefuseReason::SendsDisabled)
    );
    assert_eq!(
        decide(send_grant(), SendMode::Approve, true),
        SendDecision::HoldForApproval
    );
    assert_eq!(
        decide(send_grant(), SendMode::Allowlist, false),
        SendDecision::HoldForApproval
    );
    assert_eq!(
        decide(send_grant(), SendMode::Allowlist, true),
        SendDecision::SendNow
    );
}

#[test]
fn account_check_precedes_send_permission() {
    let g = grant(vec![other()], false);
    assert_eq!(
        decide(g, SendMode::Allowlist, true),
        SendDecision::Refuse(RefuseReason::AccountNotGranted)
    );
}

#[test]
fn text_validity_precedes_mode() {
    assert_eq!(
        decide_text(send_grant(), SendMode::Off, true, ""),
        SendDecision::Refuse(RefuseReason::EmptyText)
    );
    let long = "x".repeat(MAX_SEND_CHARS + 1);
    assert_eq!(
        decide_text(send_grant(), SendMode::Off, true, &long),
        SendDecision::Refuse(RefuseReason::TextTooLong)
    );
    // Permission checks still come before text checks.
    assert_eq!(
        decide_text(no_send_grant(), SendMode::Allowlist, true, ""),
        SendDecision::Refuse(RefuseReason::NoSendPermission)
    );
}

#[test]
fn whitespace_only_text_is_empty() {
    assert_eq!(
        decide_text(send_grant(), SendMode::Allowlist, true, " \n\t "),
        SendDecision::Refuse(RefuseReason::EmptyText)
    );
}

#[test]
fn text_limit_counts_chars_not_bytes() {
    // 'é' is 2 bytes, '😀' is 4 bytes: a byte-length check would refuse these.
    let at_limit = "é".repeat(MAX_SEND_CHARS);
    assert_eq!(
        decide_text(send_grant(), SendMode::Allowlist, true, &at_limit),
        SendDecision::SendNow
    );
    let emoji_at_limit = "😀".repeat(MAX_SEND_CHARS);
    assert_eq!(
        decide_text(send_grant(), SendMode::Allowlist, true, &emoji_at_limit),
        SendDecision::SendNow
    );
    let over = "é".repeat(MAX_SEND_CHARS + 1);
    assert_eq!(
        decide_text(send_grant(), SendMode::Allowlist, true, &over),
        SendDecision::Refuse(RefuseReason::TextTooLong)
    );
}

#[test]
fn default_mode_is_approve() {
    assert_eq!(SendMode::default(), SendMode::Approve);
}

#[test]
fn wire_forms_are_snake_case() {
    assert_eq!(
        serde_json::to_string(&SendMode::Allowlist).unwrap(),
        "\"allowlist\""
    );
    assert_eq!(
        serde_json::to_string(&SendDecision::HoldForApproval).unwrap(),
        "\"hold_for_approval\""
    );
    assert_eq!(
        serde_json::to_string(&SendDecision::Refuse(RefuseReason::NoSendPermission)).unwrap(),
        "{\"refuse\":\"no_send_permission\"}"
    );
    assert_eq!(
        serde_json::to_string(&OutboxState::Pending).unwrap(),
        "\"pending\""
    );
    assert_eq!(
        serde_json::to_string(&OutboxState::Unknown).unwrap(),
        "\"unknown\""
    );
}

#[test]
fn send_context_debug_hides_text() {
    let g = send_grant();
    let account = a();
    let ctx = SendContext {
        grant: &g,
        account: &account,
        mode: SendMode::Approve,
        allowlisted: false,
        text: "TOP-SECRET-BODY",
    };
    assert!(!format!("{ctx:?}").contains("TOP-SECRET-BODY"));
}

#[test]
fn account_spacing_is_five_seconds() {
    let mut r = RateLimiter::new();
    r.record(&a(), "c1", 0);
    assert_eq!(r.check(&a(), "c2", 4_999), Err(RetryAfterMs(1)));
    assert!(r.check(&a(), "c2", 5_000).is_ok());
}

#[test]
fn hourly_account_limit_is_twenty() {
    let mut r = RateLimiter::new();
    // 20 sends, 5s apart, each in its own chat: 0, 5_000 ... 95_000.
    for i in 0..20u64 {
        r.record(&a(), &format!("c{i}"), i * 5_000);
    }
    // The 21st must wait until the first (t=0) leaves the hour.
    assert_eq!(
        r.check(&a(), "fresh", 100_000),
        Err(RetryAfterMs(3_500_000))
    );
    assert_eq!(r.check(&a(), "fresh", 3_599_999), Err(RetryAfterMs(1)));
    assert!(r.check(&a(), "fresh", 3_600_000).is_ok());
}

#[test]
fn chat_limit_is_five_per_ten_minutes() {
    let mut r = RateLimiter::new();
    for i in 0..5u64 {
        r.record(&a(), "c1", i * 5_000);
    }
    // First event (t=0) leaves the window at 600_000.
    assert_eq!(r.check(&a(), "c1", 25_000), Err(RetryAfterMs(575_000)));
    assert!(r.check(&a(), "c2", 25_000).is_ok());
    assert!(r.check(&a(), "c1", 600_000).is_ok());
}

#[test]
fn largest_retry_wins_when_several_limits_apply() {
    let mut r = RateLimiter::new();
    for i in 0..5u64 {
        r.record(&a(), "c1", i * 5_000);
    }
    // At 20_000+1 the spacing limit is ok (1ms past 5s? last=20_000, so wait 4_999),
    // the chat limit needs 600_000 - 20_001 = 579_999. The larger one is returned.
    assert_eq!(r.check(&a(), "c1", 20_001), Err(RetryAfterMs(579_999)));
    // Spacing alone is the larger when the chat limit is not hit.
    assert_eq!(r.check(&a(), "c2", 20_001), Err(RetryAfterMs(4_999)));
}

#[test]
fn over_limit_waits_for_enough_events_to_expire() {
    // record() can be called without check() (rehydration), so n > limit is reachable.
    let mut r = RateLimiter::new();
    for i in 0..7u64 {
        r.record(&a(), "c1", i * 10_000);
    }
    // 7 events in the chat window, limit 5: need the 3rd oldest (t=20_000) to expire.
    assert_eq!(r.check(&a(), "c1", 70_000), Err(RetryAfterMs(550_000)));
}

#[test]
fn out_of_order_records_are_handled() {
    let mut r = RateLimiter::new();
    r.record(&a(), "c1", 10_000);
    r.record(&a(), "c1", 0);
    assert_eq!(r.check(&a(), "c2", 12_000), Err(RetryAfterMs(3_000)));
}

#[test]
fn clock_going_backwards_does_not_panic_and_still_counts() {
    let mut r = RateLimiter::new();
    r.record(&a(), "c1", 100_000);
    assert_eq!(r.check(&a(), "c2", 0), Err(RetryAfterMs(105_000)));
}

#[test]
fn accounts_do_not_share_limits() {
    let mut r = RateLimiter::new();
    r.record(&a(), "c1", 0);
    assert!(r.check(&other(), "c1", 1).is_ok());
}

#[test]
fn stale_events_are_pruned_on_record() {
    let mut r = RateLimiter::new();
    for i in 0..50u64 {
        r.record(&a(), &format!("c{i}"), i);
    }
    // Far in the future, everything above has expired and must not be retained.
    r.record(&a(), "late", 10_000_000);
    assert_eq!(r.tracked_events(), 2);
}

#[test]
fn limiter_debug_hides_chat_ids() {
    let mut r = RateLimiter::new();
    r.record(&a(), "15550001111@s.whatsapp.net", 0);
    assert!(!format!("{r:?}").contains("15550001111"));
}

#[test]
fn renaming_an_account_keeps_its_send_history() {
    let mut r = RateLimiter::new();
    let renamed = AccountLabel::parse("sales").unwrap();
    for t in 0..5 {
        r.record(&a(), "c@s.whatsapp.net", t * 10_000);
    }
    r.record(&other(), "c@s.whatsapp.net", 0);
    r.rename_account(&a(), &renamed);
    // Spacing and the per-chat limit both carry over to the new label.
    assert!(r.check(&renamed, "x@s.whatsapp.net", 41_000).is_err());
    assert!(r.check(&renamed, "c@s.whatsapp.net", 60_000).is_err());
    assert!(r.check(&renamed, "x@s.whatsapp.net", 60_000).is_ok());
    assert!(r.check(&a(), "c@s.whatsapp.net", 41_000).is_ok());
    assert_eq!(r.tracked_events(), 12);
}
