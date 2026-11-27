# Changelog

All notable changes to Plugboard are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [0.1.0] - Unreleased

First preview release. It has been tested end to end on one real WhatsApp number. Version 1.0 waits on a run with four numbers linked together and a 72-hour soak.

### Added

- **Linking.** Link a WhatsApp number as a linked device with a QR code (`plugboard login`) or an 8-character pairing code (`plugboard login --phone`).
- **Up to four accounts** per Mac, each with a short label. `plugboard status` shows each account's state, masked number, and chat and message counts.
- **Always-on daemon** under launchd, installed by `plugboard install` and checked by `plugboard doctor`. It reconnects on its own and sends a macOS notification on logout, ban, or replacement.
- **MCP tools for agents:** `list_accounts`, `list_chats`, `get_messages`, `search_messages`, `get_contact`, `download_media`, `send_message`, `get_send_status`, `link_account`, and event subscriptions. `plugboard connect` grants one project access to chosen accounts and registers the server with Claude Code in local scope. `--print` gives a config for other MCP clients.
- **Send controls.** Each account has a send mode (`off`, `approve`, `allowlist`). Held sends wait in the outbox for `plugboard outbox approve`. Rate limits apply per account and per chat in every mode.
- **Storage and search.** Messages are stored locally in SQLite and searchable with full-text search and filters. Sender deletes and disappearing-message timers are honoured.
- **Media.** Images, video, audio, documents, and stickers keep their metadata, and agents can download them to a cache path the daemon chooses.
- **Event subscriptions.** Agents and the owner can create durable subscriptions filtered by account, chat, and sender, and read them with `wait_for_events` and `get_events`.
- **Claude Code channel (experimental).** `plugboard connect --channel` notifies a running Claude Code session when a subscription has new events. It carries no message text.
- **Dashboard.** `plugboard dashboard` opens a local page with one card per account and counts that update live. You can link a number from the page and edit account descriptions, labels, and chat aliases there.
- **Account descriptions.** `plugboard account describe` tells agents what each number is for. They see it in `list_accounts`.
- **Account rename.** `plugboard account rename` changes a label with Touch ID. Grants, allowlists, subscriptions, and aliases follow the new name.
- **Chat aliases.** `plugboard alias` names a chat, for example `sales/lead-ravi`. Agents and commands accept the alias wherever they take a chat. An alias never changes who agents can message.
- **Takeover from wa-mcp.** The project used to be called wa-mcp. `plugboard install` stops the old daemon, moves its data, media, and logs, and points connected projects at the new binary with the access they already had.
- **Known limits on install.** A first `plugboard install` prints the known limits and points to the README.

### Security

- The daemon listens only on a Unix socket and checks the user ID of every process that connects. Its folders are `0700` and its files `0600`.
- Access is granted per project and per account. Grant tokens are stored hashed, and the daemon checks the grant on every read, subscription, event, send, and link.
- Granting access, changing send mode, adding to an allowlist, approving a held send, renaming an account, and unlinking an account need Touch ID or your macOS password.
- No MCP tool can approve a send, change send policy or allowlists, widen a grant, unlink an account, delete messages, or manage aliases.
- Everything from WhatsApp reaches agents inside an `external_untrusted` object. Descriptions you write are returned outside it.
- Sends, refusals, and policy changes are written to an audit log. Chat IDs in it are hashed with a per-install salt.
- Logs contain no message text, names, numbers, pairing codes, or tokens.
- The data folder is named `.noindex` so Spotlight skips it, and is excluded from Time Machine. Encryption at rest relies on FileVault.
- The dashboard binds `127.0.0.1` on a random port only while the command runs. It uses a one-time sign-in token swapped for an `HttpOnly`, `SameSite=Strict` cookie, and checks `Host` and `Origin` on every request. It never shows message text.

### Known limits

- Plugboard is an unofficial client built on the unofficial whatsapp-rust library. WhatsApp can ban any number used with it, so use a spare number.
- macOS only.
- An agent with unrestricted shell access as your macOS user is outside the security boundary. Add the deny rules that `plugboard connect` prints.
- Tested on one real number so far. Four numbers together and a 72-hour soak are still to run.
- Release binaries are not signed or notarized.

The "Known limits" section of the README has the full list.

[0.1.0]: https://github.com/anukkrit149/plugboard/releases/tag/v0.1.0
