//! Send policy and rate limits. Pure logic: no I/O, no clock (callers pass `now_ms`).

use crate::ids::AccountLabel;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fmt;

pub const MAX_SEND_CHARS: usize = 4096;

/// Minimum gap between two sends from one account.
const ACCOUNT_SPACING_MS: u64 = 5_000;
const ACCOUNT_HOUR_WINDOW_MS: u64 = 3_600_000;
const ACCOUNT_HOUR_LIMIT: usize = 20;
const CHAT_WINDOW_MS: u64 = 600_000;
const CHAT_LIMIT: usize = 5;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    Off,
    #[default]
    Approve,
    Allowlist,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefuseReason {
    SendsDisabled,
    NoSendPermission,
    AccountNotGranted,
    TextTooLong,
    EmptyText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SendDecision {
    SendNow,
    HoldForApproval,
    Refuse(RefuseReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutboxState {
    Pending,
    Sending,
    Sent,
    Failed,
    Denied,
    Unknown,
}

/// What a project may do. Holds no secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Grant {
    pub id: i64,
    pub project: String,
    pub accounts: Vec<AccountLabel>,
    pub can_send: bool,
}

/// Everything `decide_send` needs. `Debug` never prints `text`.
#[derive(Clone, Copy)]
pub struct SendContext<'a> {
    pub grant: &'a Grant,
    pub account: &'a AccountLabel,
    pub mode: SendMode,
    pub allowlisted: bool,
    pub text: &'a str,
}

impl fmt::Debug for SendContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendContext")
            .field("grant", &self.grant)
            .field("account", &self.account)
            .field("mode", &self.mode)
            .field("allowlisted", &self.allowlisted)
            .field("text_chars", &self.text.chars().count())
            .finish_non_exhaustive()
    }
}

/// Check order: grant account, send permission, text validity, mode.
/// Whitespace-only text counts as empty. Length is counted in `char`s.
pub fn decide_send(ctx: &SendContext<'_>) -> SendDecision {
    if !ctx.grant.accounts.contains(ctx.account) {
        return SendDecision::Refuse(RefuseReason::AccountNotGranted);
    }
    if !ctx.grant.can_send {
        return SendDecision::Refuse(RefuseReason::NoSendPermission);
    }
    if ctx.text.trim().is_empty() {
        return SendDecision::Refuse(RefuseReason::EmptyText);
    }
    if ctx.text.chars().count() > MAX_SEND_CHARS {
        return SendDecision::Refuse(RefuseReason::TextTooLong);
    }
    match ctx.mode {
        SendMode::Off => SendDecision::Refuse(RefuseReason::SendsDisabled),
        SendMode::Approve => SendDecision::HoldForApproval,
        SendMode::Allowlist if ctx.allowlisted => SendDecision::SendNow,
        SendMode::Allowlist => SendDecision::HoldForApproval,
    }
}

/// Smallest wait, in milliseconds, before a send would be allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RetryAfterMs(pub u64);

/// In-memory send rate limiter. Windows are half-open: an event at `t` stops
/// counting at exactly `t + window`. Limits: 5s between sends per account,
/// 20 per hour per account, 5 per 10 minutes per chat.
#[derive(Default)]
pub struct RateLimiter {
    /// Send times per account, ascending, within the hour window.
    accounts: HashMap<AccountLabel, VecDeque<u64>>,
    /// Send times per (account, chat), ascending, within the chat window.
    chats: HashMap<(AccountLabel, String), VecDeque<u64>>,
}

impl fmt::Debug for RateLimiter {
    /// Chat identifiers can contain phone numbers, so only counts are shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimiter")
            .field("accounts", &self.accounts.len())
            .field("chats", &self.chats.len())
            .field("events", &self.tracked_events())
            .finish()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of timestamps currently retained (diagnostics and bound checks).
    pub fn tracked_events(&self) -> usize {
        self.accounts.values().map(VecDeque::len).sum::<usize>()
            + self.chats.values().map(VecDeque::len).sum::<usize>()
    }

    /// `Ok` if a send now is allowed, else the smallest wait that satisfies
    /// every limit (the largest of the individual waits).
    pub fn check(
        &self,
        account: &AccountLabel,
        chat: &str,
        now_ms: u64,
    ) -> Result<(), RetryAfterMs> {
        let mut wait = 0u64;
        if let Some(times) = self.accounts.get(account) {
            if let Some(&last) = times.back() {
                wait = wait.max(
                    last.saturating_add(ACCOUNT_SPACING_MS)
                        .saturating_sub(now_ms),
                );
            }
            wait = wait.max(window_wait(
                times,
                ACCOUNT_HOUR_WINDOW_MS,
                ACCOUNT_HOUR_LIMIT,
                now_ms,
            ));
        }
        if let Some(times) = self.chats.get(&(account.clone(), chat.to_owned())) {
            wait = wait.max(window_wait(times, CHAT_WINDOW_MS, CHAT_LIMIT, now_ms));
        }
        if wait == 0 {
            Ok(())
        } else {
            Err(RetryAfterMs(wait))
        }
    }

    /// Moves an account's send history to its new label, so renaming an
    /// account never resets its limits.
    pub fn rename_account(&mut self, from: &AccountLabel, to: &AccountLabel) {
        if let Some(times) = self.accounts.remove(from) {
            self.accounts.insert(to.clone(), times);
        }
        let moved: Vec<(AccountLabel, String)> = self
            .chats
            .keys()
            .filter(|(account, _)| account == from)
            .cloned()
            .collect();
        for key in moved {
            if let Some(times) = self.chats.remove(&key) {
                self.chats.insert((to.clone(), key.1), times);
            }
        }
    }

    /// Record a send and drop expired timestamps, so memory stays bounded.
    pub fn record(&mut self, account: &AccountLabel, chat: &str, now_ms: u64) {
        insert_sorted(self.accounts.entry(account.clone()).or_default(), now_ms);
        insert_sorted(
            self.chats
                .entry((account.clone(), chat.to_owned()))
                .or_default(),
            now_ms,
        );
        self.accounts.retain(|_, times| {
            prune(times, ACCOUNT_HOUR_WINDOW_MS, now_ms);
            !times.is_empty()
        });
        self.chats.retain(|_, times| {
            prune(times, CHAT_WINDOW_MS, now_ms);
            !times.is_empty()
        });
    }
}

fn insert_sorted(times: &mut VecDeque<u64>, t: u64) {
    let pos = times.partition_point(|&x| x <= t);
    times.insert(pos, t);
}

fn prune(times: &mut VecDeque<u64>, window_ms: u64, now_ms: u64) {
    while times
        .front()
        .is_some_and(|&t| t.saturating_add(window_ms) <= now_ms)
    {
        times.pop_front();
    }
}

/// Wait until fewer than `limit` events remain in the window. With `n` live
/// events, the `(n - limit + 1)`-th oldest must expire.
fn window_wait(times: &VecDeque<u64>, window_ms: u64, limit: usize, now_ms: u64) -> u64 {
    let live = times.partition_point(|&t| t.saturating_add(window_ms) <= now_ms);
    let count = times.len() - live;
    if count < limit {
        return 0;
    }
    let blocking = times[live + count - limit];
    blocking.saturating_add(window_ms).saturating_sub(now_ms)
}
