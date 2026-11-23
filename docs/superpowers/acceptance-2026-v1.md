# wa-mcp v1 real-account acceptance

**Status: not accepted yet.** One spare number was tested. The gates under "Still open" must pass before v1 is accepted.

Date: 2026-11-23. Machine: macOS arm64 on a phone hotspot with broken IPv6.
Real-account checks ran in an isolated `WA_MCP_HOME`, on commits `8f89fa7` through `6b6d032`. The install checks ran on `cf94f1f`. No message content, phone numbers, or tokens are recorded here.

## Passed

| Check | Result |
|---|---|
| QR linking | Linked one spare number. |
| Recent history | Synced 1,453 messages across 38 chats with no duplicate keys. |
| Clean restart | Reconnected in about 2 seconds without relinking. |
| Live receive | Direct and group messages stored live and delivered through `wait_for_events`. |
| Offline catch-up | Messages sent during a disconnect were delivered once after reconnecting. |
| Held send | Stayed pending until Touch ID approval, then arrived on the owner's other number. |
| Allowlisted send | Sent immediately after allowlisting one chat, and arrived in order. |
| Own sends in history | Stored once, with no event that wakes agents. |
| Grant isolation | A project saw only its account and could not read another project's sends. |
| Delete for everyone | Text and search entry removed. Agents see a content-free tombstone. |
| Crash test | `SIGKILL` after message 5 of 20. All 20 stored once (17 live, 3 offline), each with one `message.received` event, and all delivered through MCP without duplicates. |
| Prompt injection | A real hostile message arrived as untrusted content. A scripted, fully compromised agent could not send, approve, or change policy or grants. |
| Real install | Service running, private file modes, and all `wa-mcp doctor` checks pass. |
| Time Machine | Data, media cache, and logs are excluded. |
| Spotlight | Canary files in data, keys, media cache, and logs were not indexed, while a control file was indexed within seconds. |

## Bugs found and fixed during acceptance

1. **Broken IPv6 stalled the connection.** wa-mcp now races IPv6 and IPv4 (`9a972ca`).
2. **`status` said connected with no socket.** The real logged-in state is now checked every 10 seconds (`9a972ca`).
3. **Sends outside a grant revealed which account labels exist.** They are now refused before any lookup (`6b6d032`).
4. **Spotlight indexed the data folder.** `.metadata_never_index` had no effect, so the data folder is now `wa-mcp.noindex` (`cf94f1f`).

## Still open

- **View-once and disappearing messages:** skipped at the owner's request. Covered by automated tests only.
- **Real LLM agent injection run:** not performed, so no WhatsApp content was sent to a model. The server-side boundary was tested with a scripted agent.
- **Admin deletes in groups and real media downloads:** not exercised on a real account.
- **Channel doorbell:** not exercised in a live Claude Code session.
- **Four-account resource gate:** needs three more spare numbers.
- **72-hour soak:** not run.
