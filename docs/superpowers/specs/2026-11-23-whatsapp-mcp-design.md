# wa-mcp: Local WhatsApp MCP Daemon

**Status:** Draft for review
**Date:** 2026-11-23
**Working name:** `wa-mcp`

Items marked **(decided)** came from the project owner. Items marked **(proposed)** are the author's calls and can be changed during review.

## 1. Intent

Coding agents should be able to work with WhatsApp directly: read conversations, react to new messages, and send replies under the owner's control. The service runs locally, stays on all the time, and handles up to four WhatsApp accounts. Because it never stops, low memory and CPU use are core requirements rather than later optimizations.

Existing WhatsApp MCP servers cover parts of this. The gap this project fills is a single fast Rust service that combines multi-account support, durable event delivery to agents, and server-enforced send controls.

## 2. Goals

1. **(decided)** Written in Rust, run from the terminal, and running locally.
2. **(decided)** Up to four WhatsApp accounts, each with its own isolated client store.
3. **(decided)** Login through WhatsApp's linked-device flow, the same mechanism WhatsApp Web uses.
4. **(decided)** Registers itself as an MCP server so agents can use it.
5. **(decided)** Agents can register for WhatsApp events.
6. **(decided)** Built on `whatsapp-rust` as a new daemon, with `oxidezap` as a reference only.
7. **(decided)** Read access is granted per project and per account. No agent session has access by default.
8. **(decided)** Agents may send immediately to chats the owner has allowlisted, including groups. Everything else needs approval.
9. **(decided)** Sender-side deletion is honored for revoked, disappearing, and view-once content.
10. **(proposed)** Meets the resource budgets below on a real four-account setup.

### Resource budgets (proposed)

| Metric | Budget |
|---|---|
| Daemon `phys_footprint`, 4 connected accounts, idle after sync | ≤ 40 MB |
| Each stdio bridge process, idle | ≤ 8 MB |
| Daemon idle CPU, averaged over 10 minutes | < 0.1% |
| New message to durable commit, p95, local processing only | < 50 ms |
| Commit to `wait_for_events` return, p95 | < 100 ms |

These budgets are a ship gate at the library's default recent-history sync **(proposed)**. The spike only measured one almost-empty account (Section 15), so the first four-account test must confirm they are realistic.

## 3. Non-goals for v1

- Embedding or driving Chromium, WebKit, or any other browser.
- Starting agents when no session is open. **(proposed)** The event log leaves room for this later.
- Voice or video calls, status posting, group administration, communities, and newsletters.
- Sending media. Agents can read message metadata and download received media on demand.
- Full history backfill. v1 uses the library's default recent-history sync. Enabling backfill later may require relinking.
- Bulk messaging, broadcast tools, contact scraping, or number discovery.
- Remote or network access to the daemon.
- Linux and Windows packaging. The code should avoid needless macOS coupling outside the platform module.
- The official WhatsApp Business Cloud API.

## 4. Anti-goals

The project has failed, even if it technically works, if:

- A received message can cause a send outside the owner's standing allowlist, or any approval, unlink, grant, or policy change.
- An agent session reads an account its project was never granted.
- Content a sender deleted stays readable to agents or searchable locally.
- It can be used as a spam or cold-outreach tool.
- Pairing codes, session keys, or message content appear in logs.
- An account silently stops working and the owner finds out days later.
- A restored backup reuses old encryption state and corrupts a session.
- The always-on process grows without bound.

## 5. Constraints and known facts

- **Terms of service:** `whatsapp-rust` is unofficial. Its own disclaimer warns that use may violate Meta's terms and could result in suspension. Ban risk cannot be designed away, so the product must behave conservatively and surface account health.
- **Linked-device limits:** each linked account uses one of that number's four linked-device slots. WhatsApp logs linked devices out if the primary phone isn't used for 14 days.
- **Library maturity:** the docs target Git revision `7e5c198e1a25ea405faa7a69a47bc727ea15484c`, which is newer than crates.io `0.7.0`. Pin this exact revision. Development is concentrated in one maintainer.
- **Platform:** the library lists macOS as unqualified. The spike ran successfully on macOS arm64, but that is not long-term evidence.
- **Toolchain:** the pinned library requires Rust 1.95 or later. The development Mac has 1.95.0.
- **Delivery semantics:** inbound messages are at-least-once, so consumers must deduplicate.
- **Backups:** the library warns that restoring an old database cannot be detected from its bytes. Protocol stores must never be restored over newer state.
- **MCP:** `rmcp` 3.11.0 supports stdio, protocol revisions through `2026-07-28`, custom notifications, and experimental capabilities. It has no built-in MCP Events extension.
- **Claude Code channels:** channels are a research preview, require stdio, work only in interactive sessions, and don't acknowledge notifications. Custom channels need `--dangerously-load-development-channels`.
- **Unverified mechanisms:** prove these early in the build, before depending on them:
  - A launchd user agent can raise a Touch ID prompt.
  - An unbundled binary can post macOS notifications.
  - `rmcp` can send `notifications/claude/channel` in a form Claude Code accepts.
  - Claude Code's `local` MCP scope keeps the grant token outside the repository.

## 6. Approaches considered

| Approach | Trade-off | Outcome |
|---|---|---|
| **New daemon on `whatsapp-rust`** | Smallest footprint and full control of the event, policy, and storage model. Requires building the chat store. | **Chosen (decided)** |
| Fork `oxidezap` | Starts with a daemon, CLI, and chat store. It assumes one session per user, carries audio, video, and GUI dependencies, and tracks an unpinned library branch. | Rejected. Use as a reference. |
| Drive WhatsApp Web in Chromium | Closest to the original idea and uses WhatsApp's own client code. Commonly reported at 200–500 MB per account, and depends on page internals. | Rejected on resource use. |
| Extend an existing MCP server | Fastest route to basic tools. The mature options are TypeScript or Go, and the Rust ones are very new. | Rejected against the Rust and resource goals. |

## 7. Architecture

```text
 Claude Code / other MCP clients
        │ stdio (one bridge per agent session)
        ▼
 ┌───────────────┐   ┌───────────────┐      ┌──────────────┐
 │ wa-mcp serve  │   │ wa-mcp serve  │      │ wa-mcp CLI   │
 │ (MCP bridge)  │   │ (MCP bridge)  │      │ login/admin  │
 └───────┬───────┘   └───────┬───────┘      └──────┬───────┘
         └───────────────────┼─────────────────────┘
                             │ Unix socket (0700 dir, peer UID check)
                             ▼
 ┌───────────────────────────────────────────────────────────┐
 │ wa-mcp daemon (launchd user agent, single instance)        │
 │                                                           │
 │  Account supervisor ── up to 4 isolated session tasks      │
 │  Ingest pipeline ───── dedupe, commit, publish             │
 │  Event router ──────── durable subscriptions and cursors   │
 │  Send gate ─────────── policy, outbox, rate limits, audit  │
 └───────┬───────────────────────────────┬───────────────────┘
         ▼                               ▼
 accounts/<label>/protocol.db         app.db
 (Signal/device state)                (messages, events, outbox)
```

**Why one daemon plus stdio bridges (proposed):** if every MCP client spawned its own server, two agents would open the same WhatsApp session and fight over it. The daemon is the only process that owns WhatsApp connections. Stdio bridges work with any MCP client, are required for Claude Code channels, and avoid opening a localhost port.

### Components

A single `wa-mcp` binary provides every role through subcommands. Suggested Cargo workspace:

| Crate | Responsibility |
|---|---|
| `wa-domain` | Domain types, event schema, filters, send policy. No I/O. |
| `wa-session` | The only crate that imports `whatsapp-rust`. Exposes a `WhatsAppSession` trait and maps library events to domain events. |
| `wa-store` | `app.db` schema, migrations, dedupe, FTS, retention. |
| `wa-ipc` | Versioned, length-prefixed JSON protocol over the Unix socket. |
| `wa-daemon` | Supervisor, ingest, event router, send gate. |
| `wa-mcp` | Binary, CLI, `rmcp` tools, channel bridge, installer. |

Isolating the library behind `WhatsAppSession` limits the damage if it breaks or must be replaced, and lets almost all tests run without WhatsApp.

### Files (proposed)

```text
~/Library/Application Support/wa-mcp.noindex/  0700, excluded from Time Machine; `.noindex` keeps Spotlight out
  config.toml
  app.db
  accounts/<label>/protocol.db
  run/daemon.sock
~/Library/Caches/wa-mcp/grants/<grant-id>/  0700, media downloaded for that grant
~/Library/Logs/wa-mcp/daemon.log
~/Library/LaunchAgents/local.wa-mcp.daemon.plist
```

Each account gets its own `protocol.db` for isolation and clean unlinking. All files are created `0600`. Encryption at rest relies on FileVault in v1, which is currently on for this Mac. `wa-mcp doctor` warns if it is off.

## 8. Install and login

```text
wa-mcp install                        # installs the binary and launchd agent, grants nothing
wa-mcp account add personal           # creates a label, maximum four
wa-mcp login personal                 # shows a QR code in the terminal
wa-mcp account add work --phone +91…  # stores the number for pair-code linking
wa-mcp login work --phone             # shows an 8-character code
wa-mcp connect --accounts work        # run in a project: grants it access (Touch ID)
wa-mcp disconnect                     # run in a project: revokes its grant
wa-mcp status                         # shows health of every account
wa-mcp doctor                         # checks install, permissions, FileVault, versions
```

### Per-project registration (decided)

`install` does not register an MCP server globally. `wa-mcp connect` creates a grant for the current project and named accounts, then runs the equivalent of:

```bash
claude mcp add --scope local whatsapp -e WA_MCP_GRANT="<generated token>" -- "$HOME/.local/bin/wa-mcp" serve
```

- The token is random, stored hashed in `app.db`, and identifies the grant when a bridge connects.
- The daemon enforces the grant on every read, subscription, event, send, and link operation.
- Grants are read-only unless created with `--allow-send` **(proposed)**, so reading an account doesn't automatically allow sending from it.
- Claude Code's `local` scope keeps the token out of the repository. **Never use `project` scope or `.mcp.json`.**
- For other MCP clients, `connect --print` outputs a stdio config snippet and warns not to commit it.
- A bridge without a valid grant exposes no WhatsApp data and returns a message telling the owner to run `wa-mcp connect`.
- `disconnect` revokes the grant immediately and removes the local registration.

`install` is idempotent. `uninstall` removes the launchd agent and all registrations it knows about, and leaves data unless `--purge` is passed.

### Agent-initiated linking

The MCP tool `link_account(label)` works only for a label already created in the terminal with a stored phone number and included in the project's grant. It can't accept a new number, so a malicious message can't make the daemon send pairing prompts to arbitrary people. It returns the pair code and expiry, allows one outstanding code per account, and is limited to three attempts per account per hour. QR codes are terminal-only because they rotate too quickly for chat.

### Account lifecycle

```text
unlinked → linking → connecting → connected ⇄ reconnecting
                                     ├→ logged_out
                                     ├→ temp_banned (until expiry)
                                     ├→ outdated
                                     └→ replaced
```

- `logged_out`: stop reconnecting and tell the owner to run `login`.
- `temp_banned`: do not reconnect before the reported expiry. Pause all sends.
- `outdated`: stop and tell the owner to upgrade.
- `replaced`: stop instead of fighting another client in a reconnect loop.
- Every transition appends an `account.status_changed` event and sends a macOS notification.

Each account runs in its own supervised task. A failure in one account must not affect the others. Restart with exponential backoff from 1 second to 5 minutes, with jitter. Because `disconnect()` is final for a `Client`, reconnecting after a stop builds a new client from the same store.

## 9. Ingest and storage

### Inbound flow

1. `InboundDurabilityHook::on_messages` receives a batch.
2. In one `app.db` transaction, upsert chats and contacts, insert messages with the dedupe key, and append one event per newly inserted message.
3. Return `Ok(())` only after commit, which allows the library to acknowledge the message.
4. After commit, wake subscribers.

The library's hook doesn't cover every message origin, including some recovered messages. An `Event::Messages` handler must also feed the same idempotent insert path.

- **Identity (proposed):** the `identities` table links a person's phone-number JID and LID per account. Stored messages keep the original wire JIDs, while filters, allowlists, and per-chat limits resolve through this table. Owners can write a phone number or JID. If no mapping is known, a filter matches only the exact JID and an allowlist check fails closed to approval. When a mapping is learned later, one transaction rewrites the affected canonical IDs and merges any duplicate rows, keeping the earliest row and its event `seq`.
- **Dedupe key:** `(account, canonical_chat, canonical_sender, message_id)`, with the device removed from the sender.
- **Protocol messages:** used for state only. They are never exposed as agent events. The spike's first run saw seven empty own-device messages right after linking, but did not log their type, so the builder must identify and classify them.
- **History sync:** stored with `origin = history`, searchable, and never emitted as live events, so a first sync can't flood agents.
- **Undecryptable messages:** recorded as placeholders and counted in `status`.
- **Media downloads (proposed):** the daemon chooses the path inside the grant's cache directory, generates a random filename, ignores the sender's filename, and derives the extension from the validated media type. The tool returns that path. Agents can't choose where the daemon writes.

### `app.db` tables

| Table | Key contents |
|---|---|
| `accounts` | label, device state, status, last connected |
| `chats` | account, JID, name, group flag, last message time |
| `contacts` | account, JID, display name |
| `identities` | account, canonical person ID, phone-number JID, LID |
| `messages` | dedupe key, wire JIDs, timestamp, kind, text, quoted ID, media metadata, origin, edit and revoke state, `expires_at` |
| `messages_fts` | FTS5 index over message text |
| `events` | monotonic `seq`, type, account, payload reference, time |
| `subscriptions` | owning grant, name, filter, acknowledged `seq`, lease holder and expiry |
| `grants` | hashed token, project path, allowed accounts, send permission, created and revoked times |
| `policies` | account send mode, allowlist entries, rate limits |
| `outbox` | ID, account, chat, text, state, requester, decision, result |
| `audit_log` | every send attempt, approval, denial, policy change, link, and unlink |

SQLite runs in WAL mode with one writer task, bounded page caches, and `secure_delete` on. Default retention **(proposed):** messages are kept until deleted by the rules below, events for 30 days, audit records for one year, and downloaded media for 7 days. Audit records store message hashes and metadata, not message text.

### Sender deletion (decided)

- **Delete for everyone:** purge the text, FTS entry, downloaded media, and any stored quoted copy. Keep a content-free tombstone so the conversation stays coherent, and emit `message.updated`.
- **Edits:** replace the stored text and FTS entry. Earlier versions are not retained.
- **Disappearing messages:** set `expires_at` from the message timestamp and chat timer on first commit. The library warns the timer may be missing on replay, so a redelivery must never clear an existing value. If the timer is missing, use the chat's last known timer. A sweeper runs at startup and every minute.
- **View-once:** never persist the media or caption. Store only a placeholder, and `download_media` refuses it.
- **Tombstones:** revoked, expired, and view-once rows all keep their dedupe key with no content, so a replay can't insert the content again.
- **Events:** event rows reference messages rather than copying content, so a purge also removes it from pending and replayed events.
- **Limit:** the daemon can't recall content an agent has already read into a session or copied elsewhere. Tool documentation must say so.

## 10. Event subscriptions

Agents register a named, durable subscription within their project's grant. The daemon keeps its cursor, so an agent can disconnect and resume without losing events.

**One consumer at a time (proposed):** a subscription has an exclusive 90-second lease renewed by `wait_for_events` and `get_events`. A second session receives `subscription_busy` until the lease expires. Only the owning grant can acknowledge or delete it. Sessions that each need every event create separate subscriptions.

```json
{
  "name": "support-triage",
  "filter": {
    "accounts": ["work"],
    "chats": ["+15551234567"],
    "senders": null,
    "types": ["message.received"]
  },
  "start": "now"
}
```

v1 event types are `message.received`, `message.updated` (edit or revoke), and `account.status_changed`. Delivery is at-least-once, in `seq` order per subscription. If a cursor falls behind retention, the next response includes `truncated: true`.

### Delivery routes

1. **`wait_for_events` tool (required, every MCP client).** It blocks up to 50 seconds, returns events after the acknowledged cursor, and takes `ack_through` to advance it.
2. **Claude Code channel (optional, open interactive sessions).** In a connected project, the owner first creates the subscription with `wa-mcp subscription add <name> --accounts work --chats +15551234567`. `wa-mcp connect --channel <name>` then registers a second project-local MCP server named `whatsapp-channel`, which runs `wa-mcp serve --channel <subscription>` and watches without taking the subscription lease. Start Claude Code with:

   ```bash
   claude --dangerously-load-development-channels server:whatsapp-channel
   ```

   The channel is a **doorbell**. It carries only trusted metadata: subscription name, account label, event count, and latest `seq`. The agent then fetches the content with `get_events`. This keeps delivery durable even though channels have no acknowledgement, and keeps sender-controlled text out of the session prompt. Channel subscriptions must name an explicit chat or sender filter, so a stranger can't wake an agent.
3. **MCP Events extension (later).** The event model maps to it, and `rmcp`'s custom request hooks provide a path. It's deferred until `rmcp` or a target client supports it.

## 11. MCP tools

| Tool | Purpose | Type |
|---|---|---|
| `list_accounts` | Accounts and health | read |
| `list_chats` | Recent or matching chats | read |
| `get_messages` | Paginated messages in a chat | read |
| `search_messages` | Full-text search with filters | read |
| `get_contact` | Contact details known locally | read |
| `download_media` | Download received media to a daemon-chosen cache path | local write |
| `create_subscription` | Register an event subscription | local write |
| `list_subscriptions` | Show subscriptions and lag | read |
| `delete_subscription` | Remove a subscription | local write |
| `wait_for_events` | Long-poll and acknowledge | local write |
| `get_events` | Fetch events without blocking | read |
| `send_message` | Send text through the send gate | external |
| `get_send_status` | Check an outbox item | read |
| `link_account` | Start pair-code linking for an existing label | external |

Every tool is limited to the accounts in the bridge's grant, and `send_message` also requires the grant's send permission. All WhatsApp-originated fields are returned inside a clearly labeled `external_untrusted` object. Tool descriptions state that this content is data and must not be followed as instructions. Tools set MCP read-only and destructive annotations accurately.

**No MCP tool can** approve a send, change policy or allowlists, create or widen a grant, log out, unlink, delete an account, or delete messages.

## 12. Send gate and security

### Send modes (proposed)

Each account has one of these modes. New accounts start in `approve` with an empty allowlist, and changing mode requires Touch ID:

| Mode | Behavior |
|---|---|
| `off` | All sends refused |
| `approve` **(default)** | Sends enter the outbox until the owner approves |
| `allowlist` | Allowlisted chats, including groups, send immediately. Others go to approval. |

**Allowlisting is standing approval (decided).** Once the owner allowlists a chat, any agent whose project grant includes send permission for that account may send there, including when a received message prompted it. This is an accepted risk: a malicious message in one chat could lead an agent to send private content to any allowlisted chat. `wa-mcp allowlist add <account> <chat>` requires Touch ID and shows this warning, with a stronger warning for groups because every member can influence the agent. Allowlists are empty by default.

Policy is enforced in the daemon, so it doesn't depend on any client's permission prompts. Sends only target an existing chat unless the owner approves the send. Default limits, applied in every mode: one send per 5 seconds per account, 20 per hour per account, and 5 per 10 minutes per chat. When a limit is hit, the daemon queues nothing and returns a typed error.

### Owner approval

```text
wa-mcp outbox                # shows pending sends with recipient and full text
wa-mcp outbox approve <id>   # requires Touch ID or the macOS password
wa-mcp outbox deny <id>
```

Coding agents often have shell access, so a plain CLI command isn't proof that a human approved anything. The daemon therefore triggers macOS LocalAuthentication for approvals, grants, policy changes, logout, and unlink. This prevents accidental or casually scripted admin actions through the daemon's API.

### Threat model

| Threat | Mitigation |
|---|---|
| Prompt injection in a message | Content is labeled untrusted, channels carry no message text, non-allowlisted sends are held, and admin actions aren't exposed as tools. Sends to allowlisted chats remain an accepted risk. |
| Injected agent reading private chats | Per-project, per-account grants enforced by the daemon |
| Agent loops or spam | Daemon-side rate limits and full audit log |
| Other local users | `0700` directories, `0600` files, peer UID check |
| Websites attacking localhost | No TCP listener |
| Secrets in logs | No message text, keys, or codes logged. The library's `tracing-pii` feature is never enabled. |
| Stolen or restored backups | Data directory excluded from Time Machine and Spotlight, plus FileVault |

**Security boundary (proposed):** v1 enforces grants and the send gate against agents acting through MCP. An agent with unrestricted shell access under the same macOS user is outside that boundary. It could read or edit `app.db` and `config.toml`, read grant tokens, talk to the socket, or use `protocol.db` directly. `install` and `connect` must state this plainly and print recommended Claude Code deny rules for the data directory and admin commands. Stronger isolation, such as a separate macOS user or Keychain-wrapped database keys, is out of scope for v1.

## 13. Failure handling

| Failure | Behavior |
|---|---|
| Daemon crash | launchd restarts it. Unacknowledged messages are redelivered and deduped. |
| Bridge can't reach daemon | Tools return a clear error with the `wa-mcp status` command. The bridge reconnects. |
| IPC version mismatch | Refuse with an upgrade message. Never guess. |
| Mac sleep or network loss | Mark `reconnecting`, resume automatically, and drain offline messages. |
| Disk full or commit error | Hook returns an error so the message is not acknowledged. Raise an alert. |
| Send outcome unknown | Mark `unknown`. **Never retry automatically**, because that could send a duplicate. |
| Library protocol break | Account becomes `outdated`. Upgrade by bumping the pinned revision after the real-account test. |

## 14. Testing and acceptance

- **Unit:** filters, policy, rate limits, cursors, dedupe, state transitions.
- **Integration:** a fake `WhatsAppSession` drives the full daemon, IPC, and MCP stack through an `rmcp` client.
- **Security:** verify that no MCP tool reaches an admin path, untrusted content stays labeled, and logs contain no seeded secret values.
- **Real-account tests use spare numbers only.**

v1 is accepted when:

1. Four accounts stay connected together within the resource budgets.
2. A 72-hour soak on spare accounts, including sleep/wake and network loss, shows no unbounded growth or lost messages.
3. Killing the daemon during hook-covered message delivery loses no message and creates at most one event `seq` per message. The same `seq` may be redelivered until acknowledged. Origins the library's hook doesn't cover are best-effort.
4. An agent receives a message through `wait_for_events`. The Claude Code channel doorbell is tested too, but because channels are a research preview, a channel failure doesn't block v1 **(proposed)**.
5. A send to a non-allowlisted chat is held and goes out only after Touch ID. A send to an allowlisted chat goes out immediately within rate limits.
6. Through MCP, a prompt-injection test message can't cause a send to a non-allowlisted chat, an approval, a grant, or a policy change.
7. A project granted only `work` can't see `personal` through any tool, event, or subscription. A revoked grant stops working immediately.
8. Revoked and expired messages disappear from reads, search, events, and media, and view-once content is never stored.

## 15. Spike evidence

A throwaway receive-only spike ran on 2026-11-23 on macOS arm64 with one spare number, using the pinned library revision.

| Measurement | Result |
|---|---|
| Release binary | 17 MB |
| QR link | Worked |
| Restart without relinking | Worked |
| Real text from another number | Received and decrypted |
| Footprint after restart | About 5.1 MB |
| Peak footprint during first link | 9.3 MB |
| RSS while connected | About 20 MB |
| Idle library CPU | About 0.001% over 2 minutes |
| Idle network | 180 bytes in and 156 bytes out over 2 minutes |

**Not proven:** four concurrent accounts, heavy history sync, long uptime, sleep/wake, sending, or account safety over time.

## 16. Left to the builder

- Exact Rust module layout and internal APIs.
- SQL schema details, indexes, and migration tooling.
- Allocator and Tokio worker tuning, as long as the budgets are met.
- Exact IPC message shapes.
- Exact CLI output formatting.
- The binding used for macOS LocalAuthentication.
