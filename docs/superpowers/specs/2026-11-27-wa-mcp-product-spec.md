# wa-mcp product spec: connect WhatsApp to coding agents

**Status:** Draft for review
**Date:** 2026-11-27
**Builds on:** [2026-11-23 engineering design](2026-11-23-whatsapp-mcp-design.md). That document stays the source of truth for the daemon, storage, and security model. This one covers the product: who it serves, what the finished tool must do, and how much of it exists today.

## 1. Problem statement

People who build with coding agents (Claude Code, Codex, Cursor, and others) can't easily let those agents work with WhatsApp. They want to send a few messages and reply quickly to a few chats. Today the options are the official WhatsApp Business Cloud API, which needs a business account, Meta approval, and per-message fees, or small single-purpose scripts that drive WhatsApp Web in a browser. No open-source tool lets a person link their own WhatsApp number, see what it's receiving, give it a meaningful name like "sales channel", and hand it to any coding agent through MCP with safe send controls.

Without this, developers either give up on WhatsApp automation or run fragile browser scripts that use hundreds of megabytes, break when the page changes, and give an agent unrestricted access to every chat.

## 2. Target users

| Persona | Who they are | What they need |
|---|---|---|
| **Solo builder** (primary) | A developer or founder who runs a small business or side project on WhatsApp and already uses a coding agent daily | Link a number in minutes, let the agent read and answer sales or support chats, stay in control of what it sends |
| **Small team operator** | Runs 2–4 numbers (sales, support, personal) from one Mac | One place to see every number's health and traffic, and clear names so the agent picks the right number and chat |
| **Open-source contributor** | Wants to extend or self-host the tool | Readable code, a license, docs, and a clear plugin point for new message types and platforms |

## 3. Goals

1. **Fast setup.** A new user goes from install to their agent reading a real WhatsApp message in **under 5 minutes**, without editing config files.
2. **Visible state.** The dashboard shows each linked number, its connection state, and its chat and message counts, updated **within 2 seconds** of a new message.
3. **Named routing.** An agent can send to and read from a chat by alias (for example `sales/lead-ravi`) **without ever seeing or typing a phone number or JID**.
4. **Safe by default.** **Zero** sends leave without owner approval or a standing allowlist entry, and no agent can read an account its project wasn't granted. These are already acceptance tests in the design and must stay green.
5. **Light enough to leave running.** With 4 accounts connected and idle, the daemon stays **≤ 40 MB** and **< 0.1% CPU**, and the dashboard adds **≤ 10 MB** while open and nothing when closed.

## 4. Non-goals

| Non-goal | Why |
|---|---|
| A hosted or multi-tenant service | The tool is local by design. Hosting other people's WhatsApp sessions creates a large security and terms-of-service burden. |
| Using the official WhatsApp Business Cloud API | It needs Meta approval and per-message billing, which is exactly what this project avoids. It could be a separate backend later. |
| Bulk messaging, broadcasts, or cold outreach | The project fails if it becomes a spam tool. Rate limits and approval stay on. |
| A full WhatsApp client in the browser (reading and replying to every chat by hand) | WhatsApp's own apps already do this. The dashboard is for setup, health, and routing. |
| An AI layer inside the tool (summaries, auto-replies, classification) | The coding agent does the understanding. The tool's job is to deliver complete, structured messages to it. |
| Voice and video calls, status posts, group administration | Out of scope, unchanged from the design. |

## 5. User stories

### Solo builder

1. As a solo builder, I want to link my WhatsApp by scanning a QR code on a local web page so that I don't need to read a QR code drawn in the terminal.
2. As a solo builder, I want to see which phone number is linked and whether it's connected so that I know my agent is getting messages.
3. As a solo builder, I want to see how many chats and messages each number has received today and in total so that I can tell the tool is working and spot when traffic stops.
4. As a solo builder, I want to name a number "sales" and add a description such as "Inbound leads from Instagram ads" so that my agent understands what that number is for.
5. As a solo builder, I want to give a chat or group a short alias such as `sales/lead-ravi` so that I can tell my agent "reply to lead-ravi" without looking up an ID.
6. As a solo builder, I want to connect my project to WhatsApp with one command or one click so that my agent gets the MCP tools immediately.
7. As a solo builder, I want held messages to show up on the dashboard with their full text and an approve button so that I can review agent sends without the terminal.
8. As a solo builder, I want my agent to receive locations, contact cards, reactions, and polls with their contents so that it can understand everything a customer sends, not just text.

### Small team operator

9. As an operator, I want all of my numbers on one screen with a health badge each so that I notice a logged-out or banned number the same day.
10. As an operator, I want to tag numbers and chats with free-form labels such as `sales`, `support`, or `vip` so that an agent can list "all VIP chats on the sales number".
11. As an operator, I want to see which projects have access to which numbers, and revoke access from the dashboard, so that I can audit what my agents can do.

### Edge cases

12. As a solo builder, when my phone has been offline for 14 days and WhatsApp unlinks the number, I want the dashboard and a macOS notification to say so and offer a relink so that I'm not silently disconnected.
13. As a solo builder, when I give two chats the same alias, I want to be refused with a clear message so that an agent never sends to the wrong chat.
14. As a solo builder, when I rename or delete an alias that an allowlist entry uses, I want the allowlist to keep pointing at the same chat so that a rename can never widen what agents may send to.
15. As a contributor on Linux, I want the daemon to run with a documented fallback for Touch ID so that I can use and develop the tool without a Mac.

## 6. Requirements

Each requirement is marked with its current state: **Done**, **Partial**, or **Not started**. Section 7 summarizes these.

### P0: must have for the first public release

#### P0-1 Link a number through the linked-device flow — **Done**

QR and pair-code linking, isolated per-account session stores, a maximum of 4 accounts, automatic reconnect, offline catch-up, and recent-history sync.

- [x] `wa-mcp login <label>` links with a QR code and `--phone` links with an 8-character code
- [x] A restart reconnects without relinking
- [x] Messages sent while offline arrive once after reconnecting
- [x] Logged-out, banned, outdated, and replaced states stop reconnect loops and notify the owner

#### P0-2 Coding-agent access over MCP — **Done**

The 14 MCP tools from the design: accounts, chats, messages, search, contacts, media download, durable subscriptions, `wait_for_events`, `get_events`, sending, send status, and agent-started linking.

- [x] Every tool is limited to the accounts in the project's grant
- [x] WhatsApp-authored text is returned inside `external_untrusted`
- [x] No tool can approve a send, change policy, widen a grant, or unlink

#### P0-3 Send controls — **Done**

Send modes (`off`, `approve`, `allowlist`), Touch ID approval, rate limits, outbox, and audit log.

- [x] A send to a non-allowlisted chat waits until the owner approves with Touch ID
- [x] A send to an allowlisted chat goes out immediately within rate limits
- [x] A send whose outcome is unknown is never retried automatically

#### P0-4 Local dashboard — **Done** (real-account check pending; linking is P0-5, editing is P0-7 and P0-8)

A local web page, opened with `wa-mcp dashboard`, showing every account and its traffic.

The design forbids a TCP listener because websites can attack localhost. The dashboard therefore needs its own protections:

- It listens on `127.0.0.1` on a random port, only while `wa-mcp dashboard` runs (proposed).
- The URL carries a random one-time token, which is swapped for an `HttpOnly`, `SameSite=Strict` cookie on first load.
- Every request checks the `Host` and `Origin` headers, which blocks DNS-rebinding and cross-site requests.
- It's read-only by default. Owner actions (approve, allowlist, grant, unlink) still require Touch ID through the daemon, exactly as the CLI does.

Acceptance criteria:

- [x] Given no accounts, the page shows an empty state with an "Add number" button (until P0-5 lands, it shows the terminal commands)
- [x] Each account card shows label, description, linked phone number (masked, for example `+91 98••• ••210`, with reveal on click), state, last connected time, chat count, messages today, total messages, and undecryptable count
- [x] Given a new message arrives, the counts update within 2 seconds without a page reload (server-sent events from the daemon)
- [x] The page renders no message text. It shows counts and chat names only, so a hostile message can't inject script or content into the owner's browser
- [x] A request with a missing token, a wrong `Host`, or a foreign `Origin` gets `403`
- [x] Closing the command stops the listener, and `lsof` shows no listening port afterward (tested as a refused connection; open event streams end too)

#### P0-5 Link from the dashboard — **Done** (real-account check pending)

- [x] "Add number" asks for a label and an optional description, then shows the rotating QR code on the page
- [x] A pair-code option asks for the phone number and shows the 8-character code
- [x] The card switches to "Connected" within 5 seconds of a successful scan
- [x] Linking a fifth number is refused with a clear message

#### P0-6 Show the linked phone number and per-account counts — **Done** (real-account check pending)

The daemon stores the account's own number after a QR or pairing-code link, and `wa-mcp status` prints the masked number and counts. The owner's Watch stream reports count changes. Number capture on a real account is still to be checked.

- [x] After any successful link, the account's own phone number is stored
- [x] The daemon exposes per-account counts (chats, groups, messages total, messages received today, last message time) through one IPC call used by both the dashboard and `wa-mcp status`
- [x] Counts come from indexed queries and return in under 50 ms with 100,000 stored messages

#### P0-7 Account names and descriptions — **Done** (real-account check pending)

Each account has a fixed label (`work`, `personal`) that agents use. The owner can describe it with `plugboard account describe` and rename it with `plugboard account rename` (Touch ID).

- [x] An account can have a free-text description of up to 280 characters, set from the CLI or dashboard
- [x] `list_accounts` returns the description so agents understand each number's purpose. Descriptions are written by the owner, so they're returned outside `external_untrusted`
- [x] Renaming a label is owner-only, requires Touch ID, and updates every grant and allowlist entry in one transaction (also subscriptions, aliases, outbox, and stored messages)

#### P0-8 Chat aliases — **Done** (real-account check pending)

An alias is an owner-chosen name for one chat or group on one account, written as `<account>/<alias>`, for example `sales/lead-ravi` or `support/vip-group`.

- [x] The owner can create, rename, and delete aliases from the CLI (`wa-mcp alias add sales/lead-ravi <chat>`) and the dashboard
- [x] Aliases are unique per account. A duplicate is refused
- [x] `send_message`, `get_messages`, and subscription filters accept an alias anywhere they accept a chat
- [x] `list_chats` returns each chat's alias when it has one
- [x] An alias stores the chat's canonical ID, not its display name, so a contact who renames themselves can't hijack it
- [x] Creating an alias never allowlists the chat. Allowlisting stays a separate Touch ID action, and the allowlist stores the chat, not the alias, so renaming an alias can't change what agents may send to
- [x] Agents can't create, change, or delete aliases. There's no MCP tool for it

#### P0-9 Open-source readiness — **Partial** (public repo created, nothing pushed yet, so CI hasn't run)

The repository has a BSD 2-Clause license, a README, a changelog, and CI and release workflows. The public repository is https://github.com/anukkrit149/plugboard; nothing is pushed yet. The command is `plugboard`; the crates keep their `wa-` names.

- [x] A license is chosen and added (see open question Q1): BSD 2-Clause
- [x] The README covers what the tool is, the terms-of-service risk, install, link, connect, the security boundary, and a 5-minute quick start
- [x] `cargo install` or a Homebrew tap installs a working binary (`cargo install --path crates/wa-mcp`; install from Git needs the public remote)
- [x] CI runs `cargo test`, `clippy`, and `fmt` on every pull request (workflow written; first run waits for the public remote)
- [x] The README and `install` both state the known limits: unofficial library, ban risk, macOS-first, and the shell-access security boundary

#### P0-10 Finish the v1 acceptance gates — **Partial**

The design's own acceptance list. One spare number passed most checks. These are still open:

- [ ] Four accounts connected together within the resource budgets
- [ ] A 72-hour soak with sleep/wake and network loss, with no unbounded growth or lost messages
- [ ] Group admin deletes and real media downloads on a real account
- [ ] The Claude Code channel doorbell in a live session (doesn't block release)

### P1: fast follows

#### P1-1 Full message contents — **Partial**

Text, captions, replies, edits, and deletes are stored in full. Images, video, audio, documents, and stickers keep metadata and can be downloaded. Everything else is reduced to a kind with no content.

| Type | Today | Required |
|---|---|---|
| Location | Kind only | Latitude, longitude, place name, and address |
| Contact card | Kind only | Display name and phone numbers from the vCard |
| Reaction | Stored as `other` | Emoji, target message ID, and reactor. Removing a reaction clears it |
| Poll | Stored as `other` | Question, options, and vote counts as they arrive |
| Buttons and list replies | Stored as `other` | The selected option's text |
| Forwarded flag | Not kept | `forwarded: true` on the message |

- [ ] Each new field is returned inside `external_untrusted`
- [ ] Each type has a mapping test with a captured stanza fixture

#### P1-2 Approve sends from the dashboard — **Not started**

- [ ] The dashboard lists held sends with recipient (alias when known), full text, requesting project, and age
- [ ] Approve and deny buttons trigger the same Touch ID prompt as the CLI
- [ ] This is the one place the dashboard shows message text. It's agent-written text, escaped, never rendered as HTML

#### P1-3 Tags on accounts and chats — **Not started**

- [ ] The owner can attach free-form tags (`sales`, `vip`, `ads-campaign-nov`) to accounts and chats
- [ ] `list_chats` can filter by tag, and subscription filters accept tags

#### P1-4 Grants view in the dashboard — **Not started**

- [ ] Shows each project path, its accounts, and whether it can send
- [ ] Revoke works from the dashboard and stops the bridge immediately

#### P1-5 Traffic history — **Not started**

- [ ] A per-account chart of messages received per day for the last 30 days
- [ ] Busiest chats this week, by count only

#### P1-6 Linux support — **Not started**

The daemon is coupled to macOS in three places: Touch ID (`owner_auth.rs`), notifications through `osascript` (`notify.rs`), and launchd (`install.rs`, `doctor.rs`).

- [ ] A systemd user unit replaces launchd on Linux
- [ ] Notifications use the freedesktop notification service
- [ ] Owner approval uses polkit or a typed confirmation phrase (see open question Q3)

#### P1-7 Agent setup for other clients — **Partial**

`wa-mcp connect` registers Claude Code. `connect --print` prints a generic stdio snippet.

- [ ] Documented, tested setup for Codex, Cursor, and VS Code

### P2: future, design for it now

| Item | What to keep in mind now |
|---|---|
| Voice-note transcription with a local model | Keep media download and message storage separate, so a transcript can be attached to a message later |
| Sending media (images, documents) | The outbox and send gate should treat a body as typed content, not only text |
| An MCP Events extension once clients support it | Keep the event model independent of `wait_for_events` |
| Starting an agent when a message arrives and no session is open | The durable event log already allows a runner to replay from a cursor |
| More than 4 numbers | The limit is a resource choice enforced by a database trigger. Keep it a constant, not an assumption spread through the code |
| An official Business Cloud API backend | Keep `WhatsAppSession` the only boundary to the network |

## 7. How much is done

| Area | State | Notes |
|---|---|---|
| Linking and connection (P0-1) | **Done** | Terminal only |
| MCP tools for agents (P0-2) | **Done** | 14 tools |
| Send controls and approval (P0-3) | **Done** | Touch ID, rate limits, audit |
| Storage, search, sender deletion | **Done** | Covered by the design, not repeated here |
| Tests | **Done** | 510 passing on 2026-11-27 |
| Real-account acceptance (P0-10) | **Partial** | 1 number passed. 4 accounts, 72-hour soak, and media remain |
| Phone number and counts (P0-6) | **Done** | In `wa-mcp status` and the Watch stream. Real-account check pending |
| Account names and descriptions (P0-7) | **Done** | Descriptions and Touch ID rename, from the CLI and the dashboard. Real-account check pending |
| Dashboard (P0-4, P0-5) | **Done** | Account cards, live counts, linking by QR or pairing code, and editing descriptions, labels, and aliases. Real-account check pending |
| Chat aliases (P0-8) | **Done** | Store, daemon, `plugboard alias`, the MCP tools, and the dashboard. Real-account check pending |
| Open-source readiness (P0-9) | **Partial** | BSD 2-Clause license, README, CI workflow, crate metadata. No public remote yet |
| Full message contents (P1-1) | **Partial** | Text and media done. Location, contacts, reactions, polls not |
| Linux (P1-6) | **Not started** | |

**Rough picture:** the engine (the hardest and riskiest part) is complete and tested. 8 of 10 P0 requirements are done and 2 are partial. What remains: pushing to the public repo and a green CI run, the real-number checklist for v0.1.0 (`docs/release/real-number-checklist.md`), and the 4-number and 72-hour runs for v1.0.

## 8. Success metrics

### Leading (first 4 weeks after the public release)

| Metric | Success | Stretch | How measured |
|---|---|---|---|
| Time from install to first message seen by an agent | ≤ 5 min | ≤ 3 min | Timed run-throughs with 5 new users |
| Setup completion: users who link a number and connect a project | 70% | 85% | Opt-in, anonymous install survey or issue template |
| Dashboard reflects a new message | ≤ 2 s p95 | ≤ 500 ms | Automated test against the fake session |
| Sends to a wrong chat caused by alias mistakes | 0 | 0 | Bug reports and audit log review |
| Install failures reported as issues | < 10% of installs | < 5% | GitHub issues labeled `install` |

### Lagging (1–3 months)

| Metric | Success | Stretch |
|---|---|---|
| GitHub stars | 500 | 2,000 |
| External contributors with a merged pull request | 5 | 15 |
| Users still running the daemon after 30 days (opt-in survey) | 40% | 60% |
| Account bans reported that trace to the tool's own behavior | 0 | 0 |

No telemetry is collected by default. Every number above comes from opt-in surveys, GitHub, or local tests.

## 9. Open questions

| # | Question | Who answers | Blocking? |
|---|---|---|---|
| Q1 | Which license: MIT/Apache-2.0 for wide use, or AGPL to keep hosted forks open? Check compatibility with `whatsapp-rust`'s license first | Owner, legal | Blocks the public release |
| Q2 | Is a localhost dashboard acceptable given the design's "no TCP listener" rule, with the protections in P0-4? The alternative is a native window, which costs more memory | Owner, engineering | Blocks P0-4 |
| Q3 | On Linux, what replaces Touch ID: polkit, a typed confirmation phrase, or a separate admin password? | Engineering | Blocks P1-6 only |
| Q4 | Should an alias be able to point at a chat that doesn't exist yet (a new lead's number), or only at chats already seen? | Owner | Blocks P0-8 |
| Q5 | Should "sales channel" metadata live on the account, the chat, or both? This spec assumes a description on accounts and aliases plus tags on chats | Owner | Non-blocking |
| Q6 | Does the dashboard need to show any message text beyond held sends, for example the last message preview per chat? Showing it raises the risk of hostile content in the browser | Owner, design | Non-blocking |
| Q7 | Should account and chat counts include history-synced messages, or only those received since linking? | Owner | Non-blocking |
| Q8 | How should the README present the terms-of-service and ban risk without scaring off legitimate users? | Owner, legal | Blocks the public release |

## 10. Timeline and phasing

There are no hard deadlines. Dependencies: the pinned `whatsapp-rust` revision, which has one main maintainer, and spare phone numbers for the acceptance gates.

| Phase | Scope | Exit criteria |
|---|---|---|
| **1. See it** | P0-6 counts and phone number, P0-7 descriptions, P0-4 read-only dashboard, P0-5 linking from the dashboard | A new user links a number from the browser and watches counts move |
| **2. Route it** | P0-8 chat aliases, alias support in MCP tools and the dashboard | An agent sends to `sales/lead-ravi` without seeing a JID |
| **3. Ship it** | P0-9 README, license, CI, packaging; P0-10 four-account and 72-hour gates | Public release tagged `v0.1.0` |
| **4. Understand more** | P1-1 full message contents, P1-2 dashboard approvals, P1-3 tags | Locations, contacts, reactions, and polls reach the agent with their contents |
| **5. Reach more people** | P1-6 Linux, P1-7 other MCP clients, P1-4 and P1-5 | Works on Ubuntu with Claude Code and one other agent |

Phases 1 and 2 can overlap once the counts IPC call (P0-6) exists, because aliases don't depend on the dashboard. Phase 3's acceptance gates can run in the background during phases 1 and 2, since they need only time and spare numbers.
