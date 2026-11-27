# Engineering spec: counts, descriptions, chat aliases, and the local dashboard

**Status:** Ready for implementation
**Date:** 2026-11-27
**Covers:** phases 1 and 2 of the [product spec](2026-11-27-wa-mcp-product-spec.md): P0-4 dashboard, P0-5 linking from the dashboard, P0-6 linked number and counts, P0-7 account descriptions, P0-8 chat aliases.
**Respects:** the [engineering design](2026-11-23-whatsapp-mcp-design.md). The daemon keeps its "no TCP listener" rule, and every owner-only action keeps its Touch ID check.

## Problem Statement

An owner who links WhatsApp to wa-mcp today can't see what it's doing. Linking happens through a QR code drawn in the terminal, `wa-mcp status` prints only a label and a state, and nothing shows which phone number is linked or how many chats and messages each account is receiving. The owner can't tell a quiet account from a broken one.

Agents also have no friendly way to address a chat. To reply to a customer, an agent must pass the account label plus a raw phone number or WhatsApp ID, and it has no way to learn what each account is for. The owner can't say "reply to lead-ravi on the sales number" and have that work.

## Solution

Four additions, built in this order:

1. **Linked number and counts.** The daemon records each account's own phone number when it links, by QR code or pairing code, and answers one request with per-account counts: chats, groups, total messages, messages today, and last message time. `wa-mcp status` prints them.
2. **Account descriptions.** The owner can give each account a short description, such as "Inbound leads from Instagram ads", and rename its label with Touch ID. Agents see the description in `list_accounts`.
3. **Chat aliases.** The owner can name a chat or group, for example `lead-ravi` on account `sales`, written `sales/lead-ravi`. Agents can pass the alias anywhere they pass a chat today. Only the owner can create or remove aliases, and an alias never grants send permission.
4. **Local dashboard.** `wa-mcp dashboard` starts a short-lived local web page that shows every account card with live counts, links new numbers by QR or pairing code, and manages descriptions and aliases. It runs in its own process, so the always-on daemon still opens no network port.

## User Stories

### Seeing accounts

1. As an owner, I want `wa-mcp status` to show each account's linked phone number, so that I know which number each label is.
2. As an owner, I want the linked number recorded after a QR link, not only after a pairing-code link, so that every account shows its number.
3. As an owner, I want each account to show its chat count and group count, so that I can tell the sync worked.
4. As an owner, I want each account to show total messages and messages received today, so that I can see traffic at a glance.
5. As an owner, I want each account to show the time of its last message, so that I notice when traffic stops.
6. As an owner, I want each account to keep showing its undecryptable message count, so that I can spot decryption trouble.
7. As an owner, I want counts to come back quickly even with 100,000 stored messages, so that status and the dashboard stay responsive.
8. As an owner, I want "messages today" to use my Mac's local day, so that the number matches what I expect.
9. As an owner, I want history-synced messages counted in totals but not in "today", so that a fresh link doesn't look like a traffic spike.

### Describing accounts

10. As an owner, I want to give an account a description of up to 280 characters, so that my agents and I remember what the number is for.
11. As an owner, I want to change or clear that description at any time without Touch ID, so that keeping it current is easy.
12. As an owner, I want to rename an account label with Touch ID, so that I can turn `work` into `sales` without relinking.
13. As an owner, I want a rename to update every grant, allowlist entry, subscription, and alias in one step, so that nothing silently breaks or widens.
14. As an owner, I want a rename to a label that already exists to be refused, so that two accounts never share a name.
15. As an agent, I want `list_accounts` to return each account's description, so that I pick the right number for a task.
16. As an owner, I want the description treated as trusted text written by me, separate from WhatsApp-authored content, so that agents can rely on it.

### Aliases

17. As an owner, I want to give a chat an alias with `wa-mcp alias add sales/lead-ravi <chat>`, so that I can refer to it by name.
18. As an owner, I want to give a group an alias the same way, so that agents can post to `support/vip-group`.
19. As an owner, I want to list all aliases, filtered by account, so that I can see what names exist.
20. As an owner, I want to rename an alias, so that I can fix a typo without recreating it.
21. As an owner, I want to remove an alias, so that old names don't linger.
22. As an owner, I want a duplicate alias on the same account refused, so that one name never means two chats.
23. As an owner, I want a second alias for an already-aliased chat refused, so that each chat has one clear name.
24. As an owner, I want the same alias allowed on different accounts, so that `sales/inbox` and `support/inbox` can both exist.
25. As an owner, I want an alias to point at the chat itself, not at its display name, so that a contact renaming themselves can't take over the alias.
26. As an owner, I want an alias to keep working when WhatsApp switches a contact between phone-number and LID addressing, so that aliases don't break silently.
27. As an owner, I want creating an alias to leave the chat's send policy unchanged, so that naming a chat never lets agents message it without approval.
28. As an owner, I want renaming or removing an alias to leave the allowlist unchanged, so that alias changes can't widen what agents may send to.
29. As an owner, I want aliases limited to lowercase letters, digits, and hyphens, up to 32 characters, so that they're unambiguous next to phone numbers and IDs.
30. As an owner, I want aliases to be possible only for chats wa-mcp has already seen, so that an alias can't become a route to a stranger's number.
31. As an agent, I want to pass an alias as the `chat` in `send_message`, so that I can reply without knowing the number.
32. As an agent, I want to pass an alias to `get_messages`, so that I can read a named chat.
33. As an agent, I want to use aliases in subscription chat filters, so that I can watch named chats.
34. As an agent, I want `list_chats` to show each chat's alias, so that I learn the names the owner gave.
35. As an agent, I want an unknown alias to return a clear `unknown_alias` error, so that I don't guess.
36. As an agent with a grant for only `sales`, I want `support/inbox` to be refused the same way as any account outside my grant, so that aliases reveal nothing about other accounts.
37. As an owner, I want no MCP tool that creates, renames, or removes aliases, so that a prompt-injected agent can't redirect a name.
38. As an owner, I want the audit log to record alias and description changes, so that I can see who changed what.

### Dashboard

39. As an owner, I want `wa-mcp dashboard` to open my browser to a local page, so that I don't have to find a URL.
40. As an owner, I want the page to show one card per account with label, description, masked phone number, state, last connected, and counts, so that I see everything at once.
41. As an owner, I want to reveal the full phone number with a click, so that it isn't on screen by default.
42. As an owner, I want counts and states to update within 2 seconds of a new message or status change without reloading, so that the page is live.
43. As an owner, I want an empty state with an "Add number" button when no accounts exist, so that first-time setup is obvious.
44. As an owner, I want to add a number by entering a label and optional description, then scanning a QR code on the page, so that linking feels like WhatsApp Web.
45. As an owner, I want the QR code to refresh as WhatsApp rotates it, so that I don't scan an expired code.
46. As an owner, I want a pairing-code option where I enter my phone number and get an 8-character code, so that I can link without a camera.
47. As an owner, I want the card to switch to "Connected" within 5 seconds of a successful link, so that I know it worked.
48. As an owner, I want a fifth account refused with a clear message, so that I understand the limit.
49. As an owner, I want to edit an account's description on the page, so that I don't need the terminal.
50. As an owner, I want to rename an account on the page, with the same Touch ID prompt as the terminal, so that the security is identical.
51. As an owner, I want to add, rename, and remove aliases on the page by picking from known chats, so that I don't need chat IDs.
52. As an owner, I want the page to never display message text, so that a hostile message can't put content or script in my browser.
53. As an owner, I want chat and contact names on the page shown as plain text, so that a name containing markup can't run.
54. As an owner, I want the page to refuse requests from other websites, so that a page I visit can't read my accounts or trigger actions.
55. As an owner, I want the page to refuse requests with a forged `Host` header, so that DNS-rebinding attacks fail.
56. As an owner, I want the access token removed from the address bar after the first load, so that it doesn't end up in browser history or screenshots.
57. As an owner, I want the page to stop working the moment I stop `wa-mcp dashboard`, so that nothing listens when I'm not using it.
58. As an owner, I want the dashboard to show a clear "daemon not running" message with the fix, so that I know what to do.
59. As an owner, I want logged-out, banned, outdated, and replaced accounts highlighted with what to do next, so that I can recover the same day.
60. As an owner on a machine where the browser can't be opened automatically, I want the URL printed in the terminal, so that I can open it myself.

## Implementation Decisions

### Process layout

- The dashboard runs as its own short-lived process, started by a new `dashboard` subcommand of the existing binary. It talks to the daemon over the existing Unix socket as an owner (CLI-role) client, exactly like the other terminal commands. The daemon gains no HTTP code and no TCP listener, so its idle memory budget and its "no TCP listener" rule are unchanged.
- The dashboard binds `127.0.0.1` on a random free port and stops listening when the command exits.
- The HTTP server uses a small, well-known Rust HTTP stack on the existing Tokio runtime. The page's HTML, CSS, and JavaScript are embedded in the binary. There's no build step and no CDN.

### Store and schema

- A new append-only migration adds a `description` column to accounts and a chat alias table. Existing migrations are never edited.
- The existing `phone` column on accounts holds the linked number for every account, filled after linking.
- The alias table stores account, alias, the chat's canonical ID, and creation time. Uniqueness: one alias per name per account, and one alias per chat per account.
- When identity merging rewrites a chat's canonical ID, it rewrites alias rows in the same transaction, the same way it already rewrites chats, allowlists, and filters.
- Renaming an account label is one transaction across accounts, grants, allowlists, subscriptions, aliases, and outbox rows. Account rows are keyed by label today, so this is done by updating each referencing table, not by adding a surrogate key.
- Counts come from one store query per account. "Today" starts at local midnight, computed by the daemon from its clock and passed in as a timestamp. "Messages today" counts only `live` and `offline` origins. Totals include history. Tombstoned messages count toward totals but not "today". New indexes are added only where the count query needs them to stay under 50 ms at 100,000 messages.

### Session boundary

- The session reports the account's own phone number once linked or connected. The real adapter takes it from the library's own device identity. The fake session lets tests set it. The daemon stores only the number, never other device details.
- No other change to the session trait.

### Daemon requests

All new requests are additive. The IPC version is bumped, because the design refuses mismatched versions rather than guessing.

| Request | Role | Touch ID | Result |
|---|---|---|---|
| Status (extended) | CLI | No | Each account adds `phone`, `description`, and `counts` |
| Set description | CLI | No | Updated account |
| Rename account | CLI | Yes | Updated account |
| Alias add | CLI | No | The alias, the chat's canonical ID, and its name |
| Alias rename | CLI | No | Updated alias |
| Alias remove | CLI | No | Removed alias |
| Alias list | CLI | No | Aliases, optionally for one account |
| Watch | CLI | No | A stream of metadata-only notices: `account.status_changed` and `account.counts_changed`, coalesced to at most one notice per account per second |
| Add account and start linking | CLI | No | Same as today's add plus login, with pairing events streamed |

- Alias add, rename, and remove don't require Touch ID, because they never change who can be messaged. Re-pointing an alias at a different chat isn't offered: the owner removes it and adds a new one. This keeps a rename from silently redirecting an agent's sends.
- Alias and description changes are written to the audit log.
- The Watch stream and the Status reply never include message text, chat names, or contact names.

### Chat references

- The domain chat reference gains an alias form alongside phone number and JID. Parsing rules: a value containing `@` is a JID, a value starting with `+` or made of digits is a phone number, and a value matching the alias pattern (lowercase letters, digits, hyphens, 1–32 characters, starting with a letter) is an alias. `account/alias` is accepted where the request has no separate account field, such as subscription filters.
- Alias resolution happens in the daemon, after the grant check and before the send gate. The send gate and allowlist always see the resolved canonical chat.
- An alias naming an account outside the bridge's grant fails with the same error as any other out-of-grant account, before any lookup. This mirrors the existing fix that stops out-of-grant sends from revealing account labels.
- An unknown alias inside the grant returns a new typed `unknown_alias` error.

### MCP tools

- `list_accounts` returns `description` as an owner-written field, outside `external_untrusted`.
- `list_chats` returns `alias` as an owner-written field, outside `external_untrusted`.
- `send_message`, `get_messages`, and `create_subscription` accept aliases through the chat reference change. Their descriptions say so.
- No new MCP tool is added. No tool can change aliases, descriptions, or labels.

### Dashboard HTTP contract

| Method and path | Purpose |
|---|---|
| `GET /?token=…` | Swaps the one-time token for a session cookie and redirects to `/` |
| `GET /` and static assets | The page |
| `GET /api/daemon` | Whether the daemon answers on its socket, so the page can show the fix when it doesn't |
| `GET /api/accounts` | Account cards: label, description, masked phone, state, last connected, counts, undecryptable count, and the fix for a problem state. `503` when the daemon isn't running |
| `GET /api/accounts/{label}/phone` | The full number, for the reveal click. `404` for an unknown label or no linked number |
| `GET /api/events` | Server-sent `account` events relayed from the daemon's Watch stream, rebuilt from known fields. The page reloads the cards on each one. Streams end when the dashboard stops |
| `POST /api/accounts` | Add an account and start linking, by QR or pairing code |
| `GET /api/accounts/{label}/pairing` | Server-sent events with QR codes as SVG, pairing codes, and the linked result |
| `PATCH /api/accounts/{label}` | Set the description, or rename (Touch ID prompt on the Mac) |
| `GET /api/chats?account=…&q=…` | Chat picker for aliases: ID, chat name, group flag, alias |
| `POST`, `PATCH`, `DELETE /api/aliases…` | Alias management |

Protection rules for every request:

- The one-time token is 32 random bytes. It's accepted once and exchanged for an `HttpOnly`, `SameSite=Strict` cookie scoped to the page. Later requests need the cookie.
- The `Host` header must be `127.0.0.1:<port>` or `localhost:<port>`. Anything else gets `403`.
- Every request that changes state must carry an `Origin` matching the page's own origin. Read requests with a foreign `Origin` also get `403`.
- Responses set a strict content security policy with no inline scripts, `X-Frame-Options: DENY`, and `Referrer-Policy: no-referrer`.
- Responses never include message text. Chat and contact names are returned as JSON strings and rendered with text-only DOM APIs.
- QR codes are rendered to SVG on the server with the encoder the terminal login already uses.

### Terminal commands

- `wa-mcp status` prints number (masked), description, and counts.
- New: `wa-mcp account describe <label> <text>`, `wa-mcp account rename <old> <new>`, `wa-mcp alias add|rename|remove|list`, `wa-mcp dashboard [--no-open]`.

## Testing Decisions

### What makes a good test here

- Tests drive the system from the outside, through a seam a real client uses, and check what that client observes. They don't reach into internal tables or private functions.
- Each test runs the real daemon and store, with the fake WhatsApp session and fake owner auth (Touch ID) standing in for the outside world.
- Security properties get negative tests: what must be refused, what must not appear in a response, what must not change.

### Seams (confirmed with the owner)

**1. Daemon socket seam (existing).** Tests open the daemon with the fake session factory and talk to it over the Unix socket as a CLI or bridge client. Prior art: the daemon server tests and their rig. Covers:

- The linked number is stored after a QR link and after a pairing-code link
- Counts: chats, groups, totals, today, last message; history excluded from today; tombstones excluded from today; local-midnight boundary using the controllable clock
- Count latency stays under 50 ms with 100,000 seeded messages
- Description set, change, clear, and 281-character rejection
- Rename refused without Touch ID approval; with approval, grants, allowlist, subscriptions, and aliases follow the new label; rename to an existing label refused
- Alias add, rename, remove, and list; duplicate name refused; second alias for the same chat refused; same name on two accounts allowed; alias for an unseen chat refused; invalid alias text refused
- An alias survives an identity merge between phone-number and LID addressing
- Adding, renaming, or removing an alias leaves send mode and allowlist unchanged
- A send through an alias to a non-allowlisted chat is held for approval; to an allowlisted chat it goes out at once
- Alias and description changes appear in the audit log
- The Watch stream emits a counts notice within 2 seconds of a fake inbound message and coalesces bursts to one notice per account per second
- Status and Watch responses contain no seeded message text or chat names
- An old-version client is refused with the upgrade message

**2. MCP bridge seam (existing).** Tests run an `rmcp` client against the bridge, which talks to a real daemon. Prior art: the bridge tests and their rig, including the check that no tool name looks like an admin action. Covers:

- `list_accounts` includes the description outside `external_untrusted`
- `list_chats` includes the alias
- `send_message`, `get_messages`, and `create_subscription` work with an alias
- An unknown alias returns `unknown_alias`
- An alias on an account outside the grant fails exactly like an out-of-grant account, with the same error text
- The tool list still contains no tool that changes aliases, descriptions, labels, grants, or policy

**3. Dashboard HTTP seam (new).** Tests start the dashboard's HTTP service in-process on a random port against a real daemon with the fake session, then send real HTTP requests. Covers:

- The token exchange sets the cookie and redirects; a reused token is refused; requests without the cookie get `403`
- A wrong `Host` gets `403`; a foreign `Origin` gets `403` on reads and writes; a write with no `Origin` gets `403`
- Security headers are present on every response
- `/api/accounts` returns masked numbers; the reveal endpoint returns the full number
- A fake inbound message produces an event on `/api/events` within 2 seconds
- Adding an account streams a QR SVG, then a linked result when the fake session reports linking; a fifth account is refused
- Pairing-code linking streams the code
- Rename through the page triggers fake owner auth, and denial leaves the label unchanged
- Alias management through the page matches the daemon seam behavior
- No response body or event contains seeded message text, even when a seeded chat name contains `<script>`
- After the service stops, the port no longer accepts connections

The page's look and layout get a manual check in a browser, not automated tests.

### Lower-level tests that stay as they are

The existing store, domain, and mapping tests keep covering their own rules. New pure rules, such as alias text validation and chat reference parsing, get small domain tests beside the existing filter and policy tests, because they're also used by the CLI and the bridge.

### Real-account check

Before calling these phases done, repeat the parts of the existing real-account acceptance that these features touch, on the same spare number: link by QR from the dashboard, check the number and counts against the phone, send through an alias to an allowlisted chat and to a held chat, and confirm the dashboard updates live.

## Out of Scope

- Approving held sends from the dashboard (product spec P1-2). The outbox stays in the terminal for now.
- Tags on accounts and chats (P1-3).
- Grants view and revoke on the dashboard (P1-4).
- Traffic charts (P1-5).
- Showing any message text or previews on the dashboard.
- Full message contents for locations, contact cards, reactions, and polls (P1-1).
- Linux support (P1-6). The dashboard itself is portable, but rename's Touch ID is not.
- Aliases for chats wa-mcp hasn't seen yet.
- Browser automation tests for the page.
- The four-account and 72-hour acceptance gates (P0-10). They need spare numbers and time, not code, and can run in parallel.
- Release packaging, README, and license (P0-9).

## Further Notes

- **Suggested build order:** counts and linked number first, because the dashboard and `status` both need them. Descriptions and aliases next, since they don't depend on the dashboard. The dashboard last.
- **Decisions this spec makes on the product spec's open questions:** Q2, the dashboard is a separate short-lived process on localhost with token, cookie, `Host`, and `Origin` checks. Q4, aliases only for chats already seen. Q6, no message text on the dashboard. Q7, totals include history and "today" doesn't. The owner can overturn any of these before implementation starts.
- **Risk:** account labels are the primary key across many tables, so rename touches the most code. If it proves messy, ship descriptions and aliases first and rename after.
- **Tracker:** this repository has no Git remote or issue tracker yet, so this spec is saved here instead of being published as an issue with the `ready-for-agent` label.
